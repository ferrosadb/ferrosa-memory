use std::str::FromStr;

use serde_json::json;
use uuid::Uuid;

use crate::storage::Storage;
use crate::types::{
    AliasEntry, AliasScopeKind, ApprovalDecision, ApprovalEntry, ArtifactKind, ClaimStatus,
    EntityEntry, EntityScope, TenantContext,
};

pub const CLAIM_ENTITY_TYPE: &str = "claim";
pub const APPROVAL_MIRROR_ENTITY_TYPE: &str = "approval_decision";
pub const ALIAS_MIRROR_ENTITY_TYPE: &str = "tool_alias";

/// A person, as an authenticated human channel identified them.
///
/// Only a person approves rules and claims (t_1e3244f0). An agent reaches this
/// server through MCP tool calls, and every one of those arrives with a
/// [`TenantContext`] whose origin names a transport (`stdio`, `http:<user>`),
/// not a person: the same HTTP credentials serve agents and the workbench
/// alike. So an approval is never derived from a `TenantContext`. It needs one
/// of these, and the only place that builds one is the control-channel
/// listener, from the controller device the gateway vouched for when the
/// session was offered (`ControlBrokerSessionView::controller_device_id`).
/// That device is a control-kind device a person approved on their account; it
/// is never read from a request body.
///
/// Nothing in `dispatch` constructs this, which is what keeps the MCP surface
/// unable to approve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HumanApprover {
    id: String,
}

impl HumanApprover {
    /// The person holding the controller device of an authenticated control
    /// session.
    pub fn control_device(device_id: Uuid) -> Self {
        Self {
            id: format!("device:{device_id}"),
        }
    }

    /// How this approver is stamped on the approval log, and how a proposal
    /// submitted from the same device is recognised as theirs.
    pub fn id(&self) -> &str {
        &self.id
    }
}

/// What a person approves, pinned to what they read.
#[derive(Debug, Clone, Copy)]
pub enum ApprovalTarget<'a> {
    /// A registry rule at the exact version the person reviewed. A newer
    /// version submitted after they opened it is not approved by this.
    Rule { rule_id: &'a str, version: i64 },
    /// A claim in the session that holds it.
    Claim { claim_id: &'a str, session_id: Uuid },
}

impl ApprovalTarget<'_> {
    fn kind(&self) -> ArtifactKind {
        match self {
            Self::Rule { .. } => ArtifactKind::Rule,
            Self::Claim { .. } => ArtifactKind::Claim,
        }
    }

    fn artifact_ref(&self) -> &str {
        match self {
            Self::Rule { rule_id, .. } => rule_id,
            Self::Claim { claim_id, .. } => claim_id,
        }
    }
}

/// Why an approval was refused. Each variant's message starts with a stable
/// name so a caller, a log search, or a test can tell them apart.
#[derive(Debug, thiserror::Error)]
pub enum ApprovalRefused {
    #[error(
        "human_approval_required: {kind} {artifact_ref} can only be approved by a person on the \
         control channel, not through an agent tool call"
    )]
    HumanChannelRequired {
        kind: ArtifactKind,
        artifact_ref: String,
    },
    #[error("self_approval: {approver} submitted {kind} {artifact_ref} and cannot also approve it")]
    SelfApproval {
        approver: String,
        kind: ArtifactKind,
        artifact_ref: String,
    },
    #[error("no_proposal: {kind} {artifact_ref} has no recorded submission to approve")]
    NoProposal {
        kind: ArtifactKind,
        artifact_ref: String,
    },
    #[error("unknown_artifact: {kind} {artifact_ref} does not exist or is not active")]
    UnknownArtifact {
        kind: ArtifactKind,
        artifact_ref: String,
    },
    #[error(
        "stale_version: rule {rule_id} is at version {current}, and the approval was for version \
         {requested}"
    )]
    StaleVersion {
        rule_id: String,
        current: i32,
        requested: i64,
    },
    #[error("review_note_required: an approval of {kind} {artifact_ref} must say why")]
    ReviewNoteRequired {
        kind: ArtifactKind,
        artifact_ref: String,
    },
    #[error(
        "not_a_decision: {decision} is not something a person decides; use approved or rejected"
    )]
    NotADecision { decision: ApprovalDecision },
    #[error(
        "duplicate_device_approval: {approver} already approved {kind} {artifact_ref} v{version}; \
         enhanced security mode needs a second person on a different device"
    )]
    DuplicateDeviceApproval {
        approver: String,
        kind: ArtifactKind,
        artifact_ref: String,
        version: i64,
    },
    /// The process does not know whether one approval or two authorizes, so
    /// it authorizes nothing (GAP-10). The message starts `not_installed`.
    #[error("{0}")]
    ModeUnknown(crate::enhanced_security::ModeError),
}

/// Whether an approval of this kind must come from a person.
///
/// Aliases are the one exception, and a deliberate one for now: an alias is
/// stored with its status before its approval is logged, and no human channel
/// can approve one yet. Gating them here would leave an alias approved in the
/// alias table with its approval refused. Tracked as its own task.
fn approval_needs_a_person(kind: ArtifactKind) -> bool {
    !matches!(kind, ArtifactKind::Alias)
}

/// Refuse an `Approved` decision that did not come through
/// [`record_human_approval`]. Logged, because a refusal nobody can find in the
/// log reads as "the approval did nothing".
pub fn refuse_agent_approval(
    ctx: &TenantContext,
    kind: ArtifactKind,
    artifact_ref: &str,
    decision: ApprovalDecision,
) -> Result<(), ApprovalRefused> {
    if !matches!(decision, ApprovalDecision::Approved) || !approval_needs_a_person(kind) {
        return Ok(());
    }
    tracing::warn!(
        tenant_id = %ctx.tenant_id,
        session_origin = %ctx.session_origin,
        %kind,
        artifact_ref,
        reason = "human_approval_required",
        "approval refused: only a person on the control channel can approve"
    );
    Err(ApprovalRefused::HumanChannelRequired {
        kind,
        artifact_ref: artifact_ref.to_string(),
    })
}

/// Who submitted an artifact: the reviewer stamped on its newest proposal.
async fn submitter_of(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    kind: ArtifactKind,
    artifact_ref: &str,
) -> anyhow::Result<Option<String>> {
    Ok(storage
        .approval_list(ctx, &kind.to_string(), artifact_ref)
        .await?
        .into_iter()
        .filter(|entry| matches!(entry.decision, ApprovalDecision::Proposed))
        .max_by_key(|entry| entry.created_at)
        .map(|entry| entry.reviewer))
}

/// Check the target exists in the form the person reviewed, and return the
/// claim entity to update when the target is a claim.
async fn reviewed_target(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    target: ApprovalTarget<'_>,
) -> anyhow::Result<Option<EntityEntry>> {
    let unknown = || ApprovalRefused::UnknownArtifact {
        kind: target.kind(),
        artifact_ref: target.artifact_ref().to_string(),
    };
    match target {
        ApprovalTarget::Rule { rule_id, version } => {
            let rule = storage.rule_get(ctx, rule_id).await?.ok_or_else(unknown)?;
            if rule.state != crate::types::RuleState::Active {
                return Err(unknown().into());
            }
            if i64::from(rule.version) != version {
                return Err(ApprovalRefused::StaleVersion {
                    rule_id: rule_id.to_string(),
                    current: rule.version,
                    requested: version,
                }
                .into());
            }
            Ok(None)
        }
        ApprovalTarget::Claim {
            claim_id,
            session_id,
        } => {
            let claim = storage
                .entity_get_by_id(ctx, session_id, claim_entity_id(claim_id))
                .await?
                .ok_or_else(unknown)?;
            Ok(Some(claim))
        }
    }
}

/// The version a claim's approval composes against: the moment the claim
/// was created, which never moves. Status decisions rewrite the claim entity
/// (advancing its timestamps) but do not change what the claim says, so a
/// claim's reviewed version is its creation, not its last status write; an
/// approval of the same claim text before and after a pending decision is
/// still an approval of the same content.
fn claim_reviewed_version(claim: &EntityEntry) -> i64 {
    claim.created_at.as_millisecond()
}

/// Record a person's decision on a rule or claim.
///
/// The only path that can write `Approved` for a rule or claim. Refuses, with
/// a named [`ApprovalRefused`] and a log line:
/// - an approval with no reason (`review_note_required`);
/// - a target that does not exist, is not active, or has moved on to a newer
///   version than the one reviewed (`unknown_artifact`, `stale_version`);
/// - an approval of something nobody submitted (`no_proposal`);
/// - in enhanced security mode, an approval by the device that submitted it
///   (`self_approval`). Default mode lets a person approve their own work.
///
/// A rejection skips the submission checks: turning down your own work is not
/// a conflict of interest.
pub async fn record_human_approval(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    approver: &HumanApprover,
    target: ApprovalTarget<'_>,
    decision: ApprovalDecision,
    review_note: &str,
) -> anyhow::Result<ApprovalEntry> {
    let kind = target.kind();
    let artifact_ref = target.artifact_ref();
    let refused = |reason: ApprovalRefused| {
        tracing::warn!(
            tenant_id = %ctx.tenant_id,
            approver = approver.id(),
            %kind,
            artifact_ref,
            %reason,
            "human approval refused"
        );
        anyhow::Error::new(reason)
    };
    if matches!(decision, ApprovalDecision::Proposed) {
        return Err(refused(ApprovalRefused::NotADecision { decision }));
    }
    // An approval can authorize, so it needs the mode; a rejection never
    // authorizes and is recorded whatever the mode.
    let enhanced = match decision {
        ApprovalDecision::Approved => {
            crate::enhanced_security::enabled().map_err(ApprovalRefused::ModeUnknown)
        }
        _ => Ok(false),
    }
    .map_err(refused)?;
    let review_note = review_note.trim();
    if review_note.is_empty() {
        return Err(refused(ApprovalRefused::ReviewNoteRequired {
            kind,
            artifact_ref: artifact_ref.to_string(),
        }));
    }
    let claim = match reviewed_target(storage, ctx, target).await {
        Ok(claim) => claim,
        Err(error) => match error.downcast::<ApprovalRefused>() {
            Ok(reason) => return Err(refused(reason)),
            Err(other) => return Err(other),
        },
    };
    if matches!(decision, ApprovalDecision::Approved) {
        let Some(submitter) = submitter_of(storage, ctx, kind, artifact_ref).await? else {
            return Err(refused(ApprovalRefused::NoProposal {
                kind,
                artifact_ref: artifact_ref.to_string(),
            }));
        };
        // Submitter exclusion is enhanced mode's (ES §4; Approvals.lean
        // `enhanced_excludes_submitter`). In the default single-approver mode
        // a person may approve their own proposal, or a solo user could never
        // activate a rule of their own (t_209b0ad3). The model also excludes
        // the submitter in default mode under a workspace policy that makes
        // knowledge promotion `strict`; no such policy exists in code yet.
        if enhanced && submitter == approver.id() {
            return Err(refused(ApprovalRefused::SelfApproval {
                approver: approver.id().to_string(),
                kind,
                artifact_ref: artifact_ref.to_string(),
            }));
        }
        // Approval is what makes a rule effective, and the effective set may
        // have changed since it was written, so stratification is checked
        // again here (t_c16aac9a). Refused with `unstratifiable_rule_set`.
        if let ApprovalTarget::Rule { rule_id, .. } = target {
            let rule = storage
                .rule_get(ctx, rule_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("rule {rule_id} vanished during approval"))?;
            let candidate = crate::datalog::parse_rules(&rule.rule_body)?;
            crate::datalog::check_rule_write_stratifies(storage, ctx, rule_id, &candidate).await?;
        }
    }

    let session_scope = match target {
        ApprovalTarget::Claim { session_id, .. } => Some(session_id),
        ApprovalTarget::Rule { .. } => None,
    };
    // Each approval is pinned to the exact version the person reviewed: the
    // rule version they named, or the claim entity's update counter at the
    // moment they decided. Two-person authorization composes approvals only
    // when they agree on kind, reference and version (U45).
    let reviewed_version = match (&claim, target) {
        (Some(claim), _) => Some(claim_reviewed_version(claim)),
        (None, ApprovalTarget::Rule { version, .. }) => Some(version),
        (None, ApprovalTarget::Claim { .. }) => None,
    };
    let entry = ApprovalEntry {
        tenant_id: ctx.tenant_id,
        approval_id: Uuid::now_v7(),
        artifact_kind: kind,
        artifact_ref: artifact_ref.to_string(),
        decision,
        review_note: Some(review_note.to_string()),
        reviewer: approver.id().to_string(),
        scope: "human:control".to_string(),
        workspace_scope: None,
        session_scope,
        mirror_entity_id: approval_mirror_entity_id(kind, artifact_ref),
        reviewed_version,
        created_at: jiff::Timestamp::now(),
    };
    if matches!(decision, ApprovalDecision::Approved)
        && let Some(version) = reviewed_version
        && enhanced
    {
        // The same device approving twice is refused. The approver's id is
        // the gateway-vouched controller device, so equality here is the
        // same device, not two people sharing a name.
        let others = storage
            .approval_list(ctx, &kind.to_string(), artifact_ref)
            .await?;
        if others.iter().any(|existing| {
            matches!(existing.decision, ApprovalDecision::Approved)
                && existing.reviewer == approver.id()
                && existing.reviewed_version == Some(version)
        }) {
            return Err(refused(ApprovalRefused::DuplicateDeviceApproval {
                approver: approver.id().to_string(),
                kind,
                artifact_ref: artifact_ref.to_string(),
                version,
            }));
        }
    }
    storage.approval_append(ctx, &entry).await?;
    storage.entity_put(ctx, &approval_entity(&entry)).await?;
    if let Some(mut claim) = claim {
        let properties = claim.properties.as_object_mut().ok_or_else(|| {
            anyhow::anyhow!(
                "claim {artifact_ref} has non-object properties; its status cannot be set"
            )
        })?;
        // An approval's decision flips the claim only when it AUTHORIZES it,
        // the same gate the runtime loader uses. In enhanced security mode a
        // first approval is one signature of two: the claim stays proposed,
        // fail-closed, until the second person decides.
        let recorded_status = if matches!(decision, ApprovalDecision::Approved)
            && !crate::expert_system::is_artifact_approved(storage, ctx, kind, artifact_ref).await?
        {
            tracing::info!(
                tenant_id = %ctx.tenant_id,
                %kind,
                artifact_ref,
                "approval recorded; authorization still pending two-person mode"
            );
            ApprovalDecision::Proposed
        } else {
            decision
        };
        properties.insert(
            "status".into(),
            serde_json::Value::String(recorded_status.to_string()),
        );
        claim.updated_at = Some(entry.created_at);
        storage.entity_put(ctx, &claim).await?;
    }
    tracing::info!(
        tenant_id = %ctx.tenant_id,
        approver = approver.id(),
        %kind,
        artifact_ref,
        %decision,
        "human approval recorded"
    );
    Ok(entry)
}

pub fn reviewer_from_ctx(ctx: &TenantContext) -> String {
    ctx.session_origin
        .split_once(':')
        .map(|(_, reviewer)| reviewer.to_string())
        .unwrap_or_else(|| ctx.session_origin.clone())
}

pub fn approval_mirror_entity_id(kind: ArtifactKind, artifact_ref: &str) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("approval-mirror:{kind}:{artifact_ref}").as_bytes(),
    )
}

pub fn claim_entity_id(claim_id: &str) -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("claim:{claim_id}").as_bytes())
}

pub fn alias_mirror_entity_id(
    alias_name: &str,
    scope_kind: AliasScopeKind,
    scope_ref: &str,
) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("alias:{alias_name}:{scope_kind}:{scope_ref}").as_bytes(),
    )
}

pub fn parse_claim_status(value: &str) -> anyhow::Result<ClaimStatus> {
    match value {
        "proposed" => Ok(ClaimStatus::Proposed),
        "approved" => Ok(ClaimStatus::Approved),
        "rejected" => Ok(ClaimStatus::Rejected),
        other => anyhow::bail!("unknown claim status: {other}"),
    }
}

pub fn parse_approval_decision(value: &str) -> anyhow::Result<ApprovalDecision> {
    match value {
        "proposed" => Ok(ApprovalDecision::Proposed),
        "approved" => Ok(ApprovalDecision::Approved),
        "rejected" => Ok(ApprovalDecision::Rejected),
        other => anyhow::bail!("unknown approval decision: {other}"),
    }
}

pub fn parse_artifact_kind(value: &str) -> anyhow::Result<ArtifactKind> {
    match value {
        "rule" => Ok(ArtifactKind::Rule),
        "claim" => Ok(ArtifactKind::Claim),
        "alias" => Ok(ArtifactKind::Alias),
        "skill" => Ok(ArtifactKind::Skill),
        other => anyhow::bail!("unknown artifact kind: {other}"),
    }
}

pub fn parse_alias_scope_kind(value: &str) -> anyhow::Result<AliasScopeKind> {
    match value {
        "global" => Ok(AliasScopeKind::Global),
        "workspace" => Ok(AliasScopeKind::Workspace),
        "session" => Ok(AliasScopeKind::Session),
        other => anyhow::bail!("unknown alias scope kind: {other}"),
    }
}

pub fn approval_entity(entry: &ApprovalEntry) -> EntityEntry {
    EntityEntry {
        tenant_id: entry.tenant_id,
        entity_id: entry.mirror_entity_id,
        session_id: entry.session_scope.unwrap_or(Uuid::nil()),
        entity_name: format!("approval:{}:{}", entry.artifact_kind, entry.artifact_ref),
        entity_type: APPROVAL_MIRROR_ENTITY_TYPE.to_string(),
        source_fold_id: None,
        context_snippet: entry
            .review_note
            .clone()
            .unwrap_or_else(|| format!("{} {}", entry.reviewer, entry.decision)),
        entity_embedding: None,
        confidence: 1.0,
        state: crate::types::MemoryState::Active,
        created_at: entry.created_at,
        description: Some(format!(
            "{} decision on {}:{} by {}",
            entry.decision, entry.artifact_kind, entry.artifact_ref, entry.reviewer
        )),
        description_embedding: None,
        tags: vec![
            "approval".into(),
            entry.artifact_kind.to_string(),
            entry.decision.to_string(),
        ],
        properties: json!({
            "artifact_kind": entry.artifact_kind,
            "artifact_ref": entry.artifact_ref,
            "decision": entry.decision,
            "review_note": entry.review_note,
            "reviewer": entry.reviewer,
            "scope": entry.scope,
            "workspace_scope": entry.workspace_scope,
            "session_scope": entry.session_scope,
            "approval_id": entry.approval_id,
        }),
        content_hash: None,
        updated_at: Some(entry.created_at),
        scope: EntityScope::Global,
        ingested_by_session: entry.session_scope,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn claim_entity(
    ctx: &TenantContext,
    claim_id: &str,
    session_id: Uuid,
    claim_text: &str,
    domain: &str,
    status: ClaimStatus,
    confidence: f64,
    source_ref: Option<&str>,
    support_count: i32,
    workspace_scope: Option<&str>,
) -> EntityEntry {
    let now = jiff::Timestamp::now();
    EntityEntry {
        tenant_id: ctx.tenant_id,
        entity_id: claim_entity_id(claim_id),
        session_id,
        entity_name: claim_id.to_string(),
        entity_type: CLAIM_ENTITY_TYPE.to_string(),
        source_fold_id: None,
        context_snippet: claim_text.to_string(),
        entity_embedding: None,
        confidence,
        state: crate::types::MemoryState::Active,
        created_at: now,
        description: Some(claim_text.to_string()),
        description_embedding: None,
        tags: vec!["claim".into(), status.to_string(), domain.to_string()],
        properties: json!({
            "claim_id": claim_id,
            "claim_text": claim_text,
            "domain": domain,
            "status": status,
            "confidence": confidence,
            "source_ref": source_ref,
            "support_count": support_count,
            "workspace_scope": workspace_scope,
            "session_scope": session_id,
        }),
        content_hash: None,
        updated_at: Some(now),
        scope: EntityScope::Session,
        ingested_by_session: Some(session_id),
    }
}

pub fn claim_status_from_entity(entry: &EntityEntry) -> ClaimStatus {
    entry
        .properties
        .get("status")
        .and_then(|value| value.as_str())
        .and_then(|value| parse_claim_status(value).ok())
        .unwrap_or(ClaimStatus::Proposed)
}

pub fn alias_scope_rank(scope_kind: AliasScopeKind) -> u8 {
    match scope_kind {
        AliasScopeKind::Session => 3,
        AliasScopeKind::Workspace => 2,
        AliasScopeKind::Global => 1,
    }
}

pub async fn latest_approval(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    kind: ArtifactKind,
    artifact_ref: &str,
) -> anyhow::Result<Option<ApprovalEntry>> {
    storage
        .approval_latest(ctx, &kind.to_string(), artifact_ref)
        .await
}

pub async fn approval_state(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    kind: ArtifactKind,
    artifact_ref: &str,
) -> anyhow::Result<Option<ApprovalDecision>> {
    Ok(latest_approval(storage, ctx, kind, artifact_ref)
        .await?
        .map(|entry| entry.decision))
}

pub async fn is_artifact_approved(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    kind: ArtifactKind,
    artifact_ref: &str,
) -> anyhow::Result<bool> {
    let entries = storage
        .approval_list(ctx, &kind.to_string(), artifact_ref)
        .await?;
    // Before startup installs the mode this refuses (GAP-10): an unknown
    // mode authorizes nothing, and the caller sees why.
    if !crate::enhanced_security::enabled()? {
        // Default mode is single-approver and stays byte-for-byte compatible
        // with PR #100: the newest decision wins.
        return Ok(matches!(
            entries.first().map(|entry| entry.decision),
            Some(ApprovalDecision::Approved)
        ));
    }
    // Enhanced security mode: two distinct approvals of the same kind,
    // reference and reviewed version, from two different approver devices.
    // A rejection of the version currently being counted resets the count,
    // matching fail-closed evaluation: the artifact must be decided again.
    let mut approved: Option<(&ApprovalEntry, std::collections::HashSet<&str>)> = None;
    for entry in &entries {
        match entry.decision {
            ApprovalDecision::Proposed => {}
            ApprovalDecision::Rejected => {
                // A later rejection over an earlier approval race voids that
                // version's pending count; approvals of a NEWER version (or
                // after a re-proposal) build a fresh count.
                let matches_counted_version = approved
                    .as_ref()
                    .map(|(first, _)| {
                        entry.reviewed_version.is_some()
                            && first.reviewed_version == entry.reviewed_version
                    })
                    .unwrap_or(false);
                if matches_counted_version {
                    approved = None;
                }
            }
            ApprovalDecision::Approved => {
                let Some((first, approvers)) = approved.as_mut() else {
                    if entry.reviewed_version.is_none() {
                        // Legacy row from before the version was recorded:
                        // it authorizes alone in default mode and never in
                        // enhanced mode, because what it reviewed is unknown.
                        continue;
                    }
                    approved = Some((
                        entry,
                        std::collections::HashSet::from([entry.reviewer.as_str()]),
                    ));
                    continue;
                };
                if first.reviewed_version == entry.reviewed_version {
                    approvers.insert(entry.reviewer.as_str());
                    if approvers.len() >= 2 {
                        return Ok(true);
                    }
                }
            }
        }
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
pub async fn record_approval(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    artifact_kind: ArtifactKind,
    artifact_ref: &str,
    decision: ApprovalDecision,
    review_note: Option<String>,
    scope: String,
    workspace_scope: Option<String>,
    session_scope: Option<Uuid>,
) -> anyhow::Result<ApprovalEntry> {
    // Proposals and rejections only. An approval of a rule or claim goes
    // through `record_human_approval`, which needs a `HumanApprover`.
    refuse_agent_approval(ctx, artifact_kind, artifact_ref, decision)?;
    let entry = ApprovalEntry {
        tenant_id: ctx.tenant_id,
        approval_id: Uuid::now_v7(),
        artifact_kind,
        artifact_ref: artifact_ref.to_string(),
        decision,
        review_note,
        reviewer: reviewer_from_ctx(ctx),
        scope,
        workspace_scope,
        session_scope,
        mirror_entity_id: approval_mirror_entity_id(artifact_kind, artifact_ref),
        // The agent path records proposals and rejections only (an approval
        // is refused upstream), so there is no reviewed version to pin here.
        reviewed_version: None,
        created_at: jiff::Timestamp::now(),
    };

    storage.approval_append(ctx, &entry).await?;
    storage.entity_put(ctx, &approval_entity(&entry)).await?;
    Ok(entry)
}

pub async fn resolve_alias(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    alias_name: &str,
    workspace_scope: Option<&str>,
    session_scope: Option<Uuid>,
) -> anyhow::Result<Option<AliasEntry>> {
    let mut aliases = storage.alias_list(ctx, alias_name).await?;
    aliases.retain(|entry| matches!(entry.status, ClaimStatus::Approved));
    aliases.sort_by(|left, right| {
        alias_scope_rank(right.scope_kind)
            .cmp(&alias_scope_rank(left.scope_kind))
            .then_with(|| right.updated_at.cmp(&left.updated_at))
    });

    Ok(aliases.into_iter().find(|entry| match entry.scope_kind {
        AliasScopeKind::Session => session_scope
            .map(|session_id| entry.scope_ref == session_id.to_string())
            .unwrap_or(false),
        AliasScopeKind::Workspace => workspace_scope
            .map(|workspace| entry.scope_ref == workspace)
            .unwrap_or(false),
        AliasScopeKind::Global => true,
    }))
}

pub fn alias_mirror_entity(entry: &AliasEntry, session_scope: Option<Uuid>) -> EntityEntry {
    EntityEntry {
        tenant_id: entry.tenant_id,
        entity_id: alias_mirror_entity_id(&entry.alias_name, entry.scope_kind, &entry.scope_ref),
        session_id: session_scope.unwrap_or(Uuid::nil()),
        entity_name: entry.alias_name.clone(),
        entity_type: ALIAS_MIRROR_ENTITY_TYPE.to_string(),
        source_fold_id: None,
        context_snippet: format!("{} -> {}", entry.alias_name, entry.canonical_tool),
        entity_embedding: None,
        confidence: 1.0,
        state: crate::types::MemoryState::Active,
        created_at: entry.created_at,
        description: Some(format!(
            "{} alias in {} scope {}",
            entry.alias_name, entry.scope_kind, entry.scope_ref
        )),
        description_embedding: None,
        tags: vec![
            "alias".into(),
            entry.scope_kind.to_string(),
            entry.status.to_string(),
        ],
        properties: json!({
            "alias_id": entry.alias_id,
            "alias_name": entry.alias_name,
            "scope_kind": entry.scope_kind,
            "scope_ref": entry.scope_ref,
            "canonical_tool": entry.canonical_tool,
            "parameter_map": entry.parameter_map,
            "fixed_arguments": entry.fixed_arguments,
            "args_templates": entry.args_templates,
            "status": entry.status,
        }),
        content_hash: None,
        updated_at: Some(entry.updated_at),
        scope: EntityScope::Global,
        ingested_by_session: session_scope,
    }
}

impl FromStr for ArtifactKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_artifact_kind(s)
    }
}

// ─── Property tests (T-P-002, T-P-003) ────────────────────────────
//
// Replaces the former `tests/property/test_expert_system_properties.py`
// pseudo-property tests (which only grepped this file's source text) with real
// proptests that drive the actual `reviewer_from_ctx`, `record_approval`,
// `alias_scope_rank`, and `resolve_alias` functions.
#[cfg(test)]
mod property_tests {
    use super::*;
    use crate::storage::mock::MockStorage;
    use proptest::prelude::*;

    fn alias_entry(
        tenant_id: Uuid,
        kind: AliasScopeKind,
        scope_ref: &str,
        updated_minutes: i64,
    ) -> AliasEntry {
        let base = jiff::Timestamp::from_second(1_700_000_000).unwrap();
        let updated_at = base
            .checked_add(jiff::Span::new().minutes(updated_minutes))
            .expect("timestamp arithmetic stays in range");
        AliasEntry {
            tenant_id,
            alias_id: Uuid::new_v4(),
            alias_name: "deploy".to_string(),
            scope_kind: kind,
            scope_ref: scope_ref.to_string(),
            canonical_tool: "deploy_tool".to_string(),
            parameter_map: json!({}),
            fixed_arguments: json!({}),
            args_templates: json!({}),
            status: ClaimStatus::Approved,
            created_at: base,
            updated_at,
        }
    }

    /// T-P-003 rank ordering, asserted via the real `alias_scope_rank` function.
    #[test]
    fn alias_scope_rank_orders_session_over_workspace_over_global() {
        assert!(
            alias_scope_rank(AliasScopeKind::Session) > alias_scope_rank(AliasScopeKind::Workspace)
        );
        assert!(
            alias_scope_rank(AliasScopeKind::Workspace) > alias_scope_rank(AliasScopeKind::Global)
        );
        assert_eq!(alias_scope_rank(AliasScopeKind::Session), 3);
        assert_eq!(alias_scope_rank(AliasScopeKind::Workspace), 2);
        assert_eq!(alias_scope_rank(AliasScopeKind::Global), 1);
    }

    proptest! {
        /// T-P-002 "approval replay preserves auth-derived state": `reviewer_from_ctx`
        /// is a pure function of `ctx.session_origin` — independent of tenant id, of
        /// any caller-supplied reviewer (there is none), and of the sequence of
        /// approval decisions recorded against it.
        #[test]
        fn reviewer_is_auth_derived_and_replay_invariant(
            origin in "[a-z:]{0,15}",
            decisions in prop::collection::vec(0u8..3, 0..6),
        ) {
            let ctx = TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: origin.clone(),
            };
            let expected = reviewer_from_ctx(&ctx);

            // Pure in ctx: same session_origin under a different tenant -> same reviewer.
            let ctx_other_tenant = TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: origin.clone(),
            };
            prop_assert_eq!(reviewer_from_ctx(&ctx_other_tenant), expected.clone());

            // Replay invariance: recording any sequence of decisions never changes
            // the auth-derived reviewer stamped on each approval.
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async {
                let store = MockStorage::new();
                for (i, tag) in decisions.iter().enumerate() {
                    let decision = match tag % 3 {
                        0 => ApprovalDecision::Proposed,
                        1 => ApprovalDecision::Approved,
                        _ => ApprovalDecision::Rejected,
                    };
                    let recorded = record_approval(
                        &store,
                        &ctx,
                        ArtifactKind::Rule,
                        &format!("rule-{i}"),
                        decision,
                        None,
                        "global".to_string(),
                        None,
                        None,
                    )
                    .await;
                    // An approval without a person is refused whatever the
                    // replay order (t_1e3244f0); the rest keep the
                    // auth-derived reviewer.
                    if matches!(decision, ApprovalDecision::Approved) {
                        assert!(recorded.is_err());
                        continue;
                    }
                    let entry = recorded.unwrap();
                    assert_eq!(entry.reviewer, expected);
                    // reviewer_from_ctx remains stable across the replay sequence.
                    assert_eq!(reviewer_from_ctx(&ctx), expected);
                }
            });
        }

        /// T-P-003 "alias scope resolution is deterministic": `resolve_alias` picks
        /// the same winner regardless of the order aliases are stored in, and that
        /// winner has the maximum `alias_scope_rank` present (ties broken by newest
        /// `updated_at`). Exercises the real comparator inside `resolve_alias`.
        ///
        /// Every entry is given a unique (scope_kind, scope_ref) so the store's own
        /// per-scope dedup never fires — what is under test is `resolve_alias`'s
        /// comparator, not `alias_put` collision handling. Global scopes match
        /// unconditionally; a single Workspace ("ws") and a single Session
        /// (session_id) entry can also match, so rank precedence is exercised.
        #[test]
        fn resolve_alias_is_permutation_invariant_and_rank_respecting(
            global_minutes in prop::collection::vec(0i64..5000, 1..6),
            include_ws in any::<bool>(),
            ws_minutes in 0i64..5000,
            include_sess in any::<bool>(),
            sess_minutes in 0i64..5000,
        ) {
            // Distinct updated_at among Global entries -> unique tie-break winner.
            let mut seen = std::collections::HashSet::new();
            let global_minutes: Vec<i64> = global_minutes
                .into_iter()
                .filter(|m| seen.insert(*m))
                .collect();
            prop_assume!(!global_minutes.is_empty());

            let tenant_id = Uuid::new_v4();
            let session_id = Uuid::new_v4();
            let mut entries: Vec<AliasEntry> = global_minutes
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    alias_entry(tenant_id, AliasScopeKind::Global, &format!("g{i}"), *m)
                })
                .collect();
            if include_ws {
                entries.push(alias_entry(tenant_id, AliasScopeKind::Workspace, "ws", ws_minutes));
            }
            if include_sess {
                let sref = session_id.to_string();
                entries.push(alias_entry(tenant_id, AliasScopeKind::Session, &sref, sess_minutes));
            }

            // Expected winner derived via the real `alias_scope_rank`: highest rank
            // present, then newest updated_at.
            let max_rank = entries
                .iter()
                .map(|e| alias_scope_rank(e.scope_kind))
                .max()
                .unwrap();
            let expected = entries
                .iter()
                .filter(|e| alias_scope_rank(e.scope_kind) == max_rank)
                .max_by_key(|e| e.updated_at)
                .unwrap()
                .clone();

            let ctx = TenantContext {
                tenant_id,
                session_origin: "tester".into(),
            };
            let rt = tokio::runtime::Runtime::new().unwrap();
            let (forward, reversed) = rt.block_on(async {
                let store_a = MockStorage::new();
                for e in entries.iter() {
                    store_a.alias_put(&ctx, e).await.unwrap();
                }
                let forward = resolve_alias(&store_a, &ctx, "deploy", Some("ws"), Some(session_id))
                    .await
                    .unwrap();

                let store_b = MockStorage::new();
                for e in entries.iter().rev() {
                    store_b.alias_put(&ctx, e).await.unwrap();
                }
                let reversed = resolve_alias(&store_b, &ctx, "deploy", Some("ws"), Some(session_id))
                    .await
                    .unwrap();
                (forward, reversed)
            });

            let forward = forward.expect("a matching alias must resolve");
            let reversed = reversed.expect("a matching alias must resolve");
            // Permutation invariance: identical winner regardless of store order.
            prop_assert_eq!(forward.alias_id, reversed.alias_id);
            // Winner respects rank then recency.
            prop_assert_eq!(forward.alias_id, expected.alias_id);
            prop_assert_eq!(alias_scope_rank(forward.scope_kind), max_rank);
        }
    }
}
